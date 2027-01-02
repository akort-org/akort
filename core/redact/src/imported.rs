use crate::additions::{BEGIN, END, find_additions, own_end};
use crate::{BearerPrefixes, REDACTED, redact_session_text, spans};

/// The work can grow with the square of the length, and ordinary messages are far shorter.
const MAX_BYTES: usize = 256 * 1024;

/// The text was not checked, so there is none to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooLong {
    pub bytes: usize,
}

/// Text of an imported session with its secrets hidden.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct ImportedText {
    pub text: String,
    /// `false` if nothing proves where one of the secrets ends, so that more may be hidden than the secrets.
    pub complete: bool,
}

/// Hides what [`redact_session_text`] hides and then more, as the documentation of the crate says.
///
/// The second part sees only the output of the first and answers with places in it, so it can show nothing.
pub fn redact_imported_text(
    text: &str,
    prefixes: BearerPrefixes<'_>,
) -> Result<ImportedText, TooLong> {
    if text.len() > MAX_BYTES {
        return Err(TooLong { bytes: text.len() });
    }
    let base = redact_session_text(text, prefixes);
    let shown = base.text.as_str();
    // What leaked stands behind the key's marker. Which one that is cannot be told, so it is the first.
    let cut = closes_a_key_wrongly(text).then(|| shown.find(REDACTED).unwrap_or(0));
    let mut added = find_additions(&shown[..cut.unwrap_or(shown.len())]);
    added.ranges.extend(cut.map(|at| at..shown.len()));
    let complete = base.complete
        && !added.has_open_end
        && cut.is_none()
        && !ends_in_an_open_value(text, shown);
    if !added.ranges.is_empty() {
        // The markers that are there already, so that a place beside one shares it.
        let markers = shown.match_indices(REDACTED);
        let markers = markers.map(|(at, marker)| at..at + marker.len());
        added.ranges.extend(markers);
    }
    Ok(ImportedText {
        text: spans::replace(shown, added.ranges, REDACTED).into_owned(),
        complete,
    })
}

/// Whether the base took a closing line for the one of a key although it is not the key's own, alone on its line.
///
/// It goes from key to key as the base does. Where the base found no closing line, it hid all to the end.
fn closes_a_key_wrongly(text: &str) -> bool {
    const PRIVATE_KEY: &str = "PRIVATE KEY-----";

    let mut rest = text;
    while let Some(begin) = rest.find(BEGIN) {
        rest = &rest[begin + BEGIN.len()..];
        let (header, body) = rest.split_at(rest.find('\n').unwrap_or(rest.len()));
        let Some(marker) = header.find(PRIVATE_KEY) else {
            continue;
        };
        let header = &header[..marker + PRIVATE_KEY.len()];
        let label = header.rsplit(BEGIN).next().unwrap_or(header);
        let taken = body.find(END).and_then(|end| {
            let marker = body[end..].find(PRIVATE_KEY)?;
            Some(end + marker + PRIVATE_KEY.len())
        });
        let Some(taken) = taken else {
            return false;
        };
        if own_end(body, label) != Some(taken) {
            return true;
        }
        rest = &body[taken..];
    }
    false
}

/// Whether the base took an escaped quote at the very end for the one that closes the last value.
fn ends_in_an_open_value(text: &str, shown: &str) -> bool {
    ['"', '\''].into_iter().any(|quote| {
        text.strip_suffix(quote).is_some_and(|value| {
            let escapes = value.bytes().rev().take_while(|b| *b == b'\\').count();
            escapes % 2 == 1 && shown.ends_with(&format!("{quote}{REDACTED}{quote}"))
        })
    })
}
