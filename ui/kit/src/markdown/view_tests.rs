use super::*;
use crate::markdown::{SourceText, inline};

fn styles(raw: &str) -> Vec<(String, HighlightStyle)> {
    let inline = inline(&SourceText::from(raw));
    let highlights = highlights(&inline, &[]);
    let styled = highlights.into_iter();
    styled
        .map(|(range, style)| (inline.text[range].to_owned(), style))
        .collect()
}

#[test]
fn every_mark_has_a_look_of_its_own() {
    let one = |raw: &str| {
        let styles = styles(raw);
        assert_eq!(styles.len(), 1, "{raw}");
        styles[0].1
    };
    assert_eq!(one("**a**").font_weight, Some(FontWeight::SEMIBOLD));
    assert_eq!(one("*a*").font_style, Some(FontStyle::Italic));
    assert!(one("~~a~~").strikethrough.is_some());
    assert!(one("`a`").background_color.is_some());
    assert!(one("[a](https://b)").underline.is_some());
    assert!(one("https://b").underline.is_some());
    assert!(styles("plain words").is_empty());
}

#[test]
fn nested_marks_add_up_without_overlap() {
    let styles = styles("**a `b` [c](https://d)** e");
    let shown: Vec<&str> = styles.iter().map(|(text, _)| text.as_str()).collect();
    assert_eq!(shown, ["a ", "b", " ", "c"]);
    let is_bold = |(_, style): &(String, HighlightStyle)| style.font_weight.is_some();
    assert!(styles.iter().all(is_bold));
    assert!(styles[1].1.background_color.is_some());
    assert!(styles[3].1.underline.is_some());
}
