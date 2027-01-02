use std::borrow::Cow;
use std::ops::Range;

/// `text` with every span replaced by `marker`; spans that overlap or touch share one marker.
pub(crate) fn replace<'a>(
    text: &'a str,
    mut spans: Vec<Range<usize>>,
    marker: &str,
) -> Cow<'a, str> {
    if spans.is_empty() {
        return Cow::Borrowed(text);
    }
    spans.sort_by_key(|span| span.start);
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut after_marker = false;
    for span in spans {
        if !after_marker || span.start > copied {
            out.push_str(&text[copied..span.start]);
            out.push_str(marker);
            after_marker = true;
        }
        copied = copied.max(span.end);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}
