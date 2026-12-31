use super::*;

/// Blocks as `kind: text`, which leaves the source positions out.
fn blocks(text: &str, line_breaks: LineBreaks) -> Vec<String> {
    let mut prose = Prose::new(line_breaks);
    lines(text).for_each(|line| prose.push(line));
    let describe = |block: Block| match block {
        Block::Heading { level, text } => format!("h{level}: {}", &*text),
        Block::Paragraph(text) => format!("p: {}", &*text),
        Block::Item {
            depth,
            marker,
            text,
        } => format!("{depth}{marker} {}", &*text),
        Block::Quote(text) => format!("q: {}", &*text),
        Block::Rule => "rule".to_owned(),
    };
    prose.take().into_iter().map(describe).collect()
}

fn read(raw: &str) -> Inline {
    inline(&SourceText::from(raw))
}

/// The plain text and each mark with its text, outer marks last.
fn marks(raw: &str) -> (String, Vec<(MarkKind, String)>) {
    let inline = read(raw);
    let marks = inline.marks.iter();
    let marks = marks.map(|m| (m.kind.clone(), inline.text[m.range.clone()].to_owned()));
    let marks = marks.collect();
    (inline.text.to_string(), marks)
}

fn assert_as_typed(raw: &str) {
    assert_eq!(marks(raw), (raw.to_owned(), Vec::new()));
}

fn link(url: &str) -> MarkKind {
    MarkKind::Link(url.to_owned().into())
}

#[test]
fn lists_nest_and_quotes_and_headings_stand_alone() {
    let text = "# Title\nintro\n- a\n  more\n  - b\n    - c\n1. d\n\n> q\n> r\n---\n## End";
    let kept = [
        "h1: Title",
        "p: intro",
        "0• a\nmore",
        "1• b",
        "2• c",
        "01. d",
        "q: q\nr",
        "rule",
        "h2: End",
    ];
    assert_eq!(blocks(text, LineBreaks::Kept), kept);
    let joined = blocks(text, LineBreaks::Joined);
    assert_eq!((&*joined[2], &*joined[6]), ("0• a more", "q: q r"));
}

#[test]
fn chat_keeps_line_breaks_and_indents_that_docs_join() {
    let text = "one  \n    two\n\n\nthree";
    assert_eq!(
        blocks(text, LineBreaks::Kept),
        ["p: one\n    two", "p: three"]
    );
    assert_eq!(blocks(text, LineBreaks::Joined), ["p: one two", "p: three"]);
    assert_eq!(blocks("> a\n>\n> b\n>", LineBreaks::Kept), ["q: a\n\nb"]);
    assert_eq!(
        blocks("#hash\n####### seven\n-dash", LineBreaks::Joined).len(),
        1
    );
    assert_eq!(blocks("", LineBreaks::Kept), Vec::<String>::new());
}

#[test]
fn every_line_end_ends_one_line() {
    let read: Vec<_> = lines("a\r\nb\rc\n\nd\n")
        .map(|l| (l.text, l.start))
        .collect();
    assert_eq!(read, [("a", 0), ("b", 3), ("c", 5), ("", 7), ("d", 8)]);
}

#[test]
fn a_fence_is_closed_only_by_enough_backticks_alone() {
    let text = "````rust\n```\n```` x\n````\nafter";
    let all: Vec<Line<'_>> = lines(text).collect();
    let code = take_fenced(&all).expect("a fence");
    assert_eq!((code.fence.ticks, code.fence.language), (4, Some("rust")));
    let body: Vec<&str> = code.body.iter().map(|line| line.text).collect();
    assert_eq!(body, ["```", "```` x"]);
    assert_eq!(code.used, 4);
    let open: Vec<Line<'_>> = lines("```\na").collect();
    let code = take_fenced(&open).expect("a fence");
    assert_eq!((code.body.len(), code.used), (1, 2));
    let words: Vec<Line<'_>> = lines("```a``` b").collect();
    assert!(take_fenced(&words).is_none());
}

#[test]
fn marks_are_taken_out_of_the_text() {
    use MarkKind::{Bold, Code, Italic, Strikethrough};
    let (text, found) = marks("**b** *i* _j_ __c__ ~~s~~ `x*y*` ``a`b``");
    assert_eq!(text, "b i j c s x*y* a`b");
    let expected = [
        (Bold, "b"),
        (Italic, "i"),
        (Italic, "j"),
        (Bold, "c"),
        (Strikethrough, "s"),
        (Code, "x*y*"),
        (Code, "a`b"),
    ];
    assert_eq!(found, expected.map(|(kind, text)| (kind, text.to_owned())));

    let both = marks("***x*** and *a **b***");
    let expected = [(Italic, "x"), (Bold, "x"), (Bold, "b"), (Italic, "a b")];
    let expected = expected.map(|(kind, text)| (kind, text.to_owned()));
    assert_eq!(both, ("x and a b".to_owned(), expected.to_vec()));
}

#[test]
fn text_that_only_looks_like_marks_stays_as_typed() {
    for raw in [
        "snake_case and _private_field",
        "__init__.py",
        "2 * 3 and 4 * 5",
        "2*3*4",
        "src/*.rs, lib/*.rs",
        "**open and *open and ~~open",
        "`open and [open](",
        "list[0](a) and [ ] todo",
        "~one~ and ****",
        "🚀 *é",
    ] {
        assert_as_typed(raw);
    }
}

#[test]
fn only_web_urls_become_links() {
    let labelled = marks("see [the `docs`](https://a.b/c_(d) \"Title\").");
    assert_eq!(labelled.0, "see the docs.");
    let kinds: Vec<_> = labelled.1.iter().map(|(kind, _)| kind.clone()).collect();
    assert_eq!(kinds, [MarkKind::Code, link("https://a.b/c_(d)")]);

    let bare = marks("(https://a.b/_x_/y), HTTP://c.d. **https://e.f**");
    assert_eq!(bare.0, "(https://a.b/_x_/y), HTTP://c.d. https://e.f");
    let urls: Vec<_> = bare.1.iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(
        urls,
        [
            "https://a.b/_x_/y",
            "HTTP://c.d",
            "https://e.f",
            "https://e.f"
        ]
    );

    for (raw, shown) in [
        ("[x](javascript:alert(1))", "x (javascript:alert(1))"),
        ("[x](file:///etc/passwd)", "x (file:///etc/passwd)"),
        ("[a.rs](src/a.rs:3)", "a.rs (src/a.rs:3)"),
        ("[x](https://a\u{202e}b.c)", "x (https://a\u{202e}b.c)"),
    ] {
        let (text, found) = marks(raw);
        assert_eq!(text, shown);
        assert!(
            !found
                .iter()
                .any(|(kind, _)| *kind == link("javascript:alert(1)"))
        );
        assert!(!found.iter().any(|(_, text)| text == "x"), "{raw}");
    }
}

#[test]
fn a_web_url_is_complete_and_shows_all_of_itself() {
    for url in [
        "https://a.b",
        "HTTPS://a.b/?q=1",
        "http://localhost:3000",
        "http://[::1]/",
    ] {
        assert_eq!(web_url(url), Some(url));
    }
    for other in [
        "javascript:alert(1)",
        "https:a.b",
        "https://",
        "https:///etc",
        " https://a.b",
        "https://a.b/ x",
        "https://a\n.b",
        "https://a\u{200b}.b",
        "ftp://a.b",
        "",
    ] {
        assert_eq!(web_url(other), None, "{other:?}");
    }
}

/// Every shown character that is not a line break stands at its source position.
fn assert_positions(source: &str, shown: &SourceText) {
    for (at, c) in shown.char_indices().filter(|(_, c)| *c != '\n') {
        let place = shown.source_of(at);
        assert!(
            source[place..].starts_with(c),
            "{c:?} at {at} in {source:?}"
        );
    }
}

#[test]
fn shown_text_leads_back_to_the_source() {
    let source =
        "é **one** `two`\r\n  three [f_o_ur](https://a.b)\r\n\r\n> *fünf*\r> six 🚀\n- a\n  _b_ x";
    let mut prose = Prose::new(LineBreaks::Kept);
    lines(source).for_each(|line| prose.push(line));
    let texts: Vec<SourceText> = prose
        .take()
        .into_iter()
        .filter_map(|block| match block {
            Block::Heading { text, .. }
            | Block::Paragraph(text)
            | Block::Item { text, .. }
            | Block::Quote(text) => Some(text),
            Block::Rule => None,
        })
        .collect();
    assert_eq!(texts.len(), 3);
    for text in &texts {
        assert_positions(source, text);
        assert_positions(source, &inline(text).text);
    }
    let first = inline(&texts[0]).text;
    assert_eq!(&*first, "é one two\n  three f_o_ur");
    assert_eq!(first.source_of(0), 0);
    let three = first.find("three").expect("shown");
    assert_eq!(first.source_of(three), source.find("three").expect("typed"));
    assert_eq!(&source[texts[1].source_range()], "*fünf*\r> six 🚀");
}

#[test]
fn copied_lines_cover_their_source() {
    let source = "x\r\na\r\n\r\n";
    let code = SourceText::from_lines(lines(source).skip(1));
    assert_eq!(&*code, "a\n");
    assert_eq!(&source[code.source_range()], "a\r\n");
    assert_eq!(SourceText::default().source_range(), 0..0);
}

#[test]
fn hostile_text_is_read_in_bounded_time() {
    let begun = std::time::Instant::now();
    for piece in [
        "*a ",
        "_a ",
        "[",
        "[a](",
        "`a ``b ",
        "*_",
        "**a *b ",
        "https://a) ",
        "~~a",
        "[[](",
    ] {
        let raw = piece.repeat(10_240 / piece.len());
        assert!(!read(&raw).text.is_empty());
    }
    assert!(begun.elapsed() < std::time::Duration::from_secs(20));
}
