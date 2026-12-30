/// `text` with every agent or bridge bearer replaced by `[redacted]`, for any sink that may carry child output.
pub fn redact_bearers(text: &str) -> std::borrow::Cow<'_, str> {
    let mut spans = bearer_spans(text).peekable();
    if spans.peek().is_none() {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for span in spans {
        out.push_str(&text[copied..span.start]);
        out.push_str("[redacted]");
        copied = span.end;
    }
    out.push_str(&text[copied..]);
    std::borrow::Cow::Owned(out)
}

/// Whether `c` can continue an agent or bridge bearer; both prefixes are made only of such chars.
pub fn is_bearer_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == ':'
}

/// Byte ranges of every agent or bridge bearer in `text`, prefix included, in order and non-overlapping.
pub fn bearer_spans(text: &str) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    let prefixes = [
        crate::identity::AGENT_TOKEN_PREFIX,
        crate::identity::BRIDGE_TOKEN_PREFIX,
    ];
    let mut from = 0;
    // Next match per prefix; `None` once a prefix is exhausted, so each prefix is scanned once overall.
    let mut next = prefixes.map(|prefix| text.find(prefix));
    std::iter::from_fn(move || {
        for (slot, prefix) in next.iter_mut().zip(prefixes) {
            if let Some(at) = *slot
                && at < from
            {
                *slot = text[from..].find(prefix).map(|found| from + found);
            }
        }
        let (start, prefix_len) = next
            .iter()
            .zip(prefixes)
            .filter_map(|(at, prefix)| at.map(|at| (at, prefix.len())))
            .min_by_key(|(at, _)| *at)?;
        let token = start + prefix_len;
        let end = text[token..]
            .find(|c: char| !is_bearer_char(c))
            .map_or(text.len(), |end| token + end);
        from = end;
        Some(start..end)
    })
}
