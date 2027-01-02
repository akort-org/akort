use std::borrow::Cow;
use std::fmt;
use std::ops::Range;

use crate::matcher::{Offsets, cover};
use crate::names::is_auth_scheme;
use crate::{REDACTED, REDACTED_UPPERCASE, shapes, spans};

/// Secrets the caller knows, each also in the forms in which JSON text carries it.
///
/// Redacted text shows no part of an occurrence, and holds no known form unless it is just the marker.
#[derive(Clone, Default)]
pub struct KnownValues {
    forms: Vec<String>,
}

impl KnownValues {
    pub fn add(&mut self, value: &str) {
        if value.is_empty() {
            return;
        }
        let quoted = serde_json::Value::from(value).to_string();
        // Trims an escaped last quote as well, so text cut inside that escape still matches.
        let escaped = quoted.trim_matches('"');
        for form in [
            value.to_owned(),
            escaped.to_owned(),
            escaped.replace('/', "\\/"),
        ] {
            if !self.forms.contains(&form) {
                self.forms.push(form);
            }
        }
    }

    /// Adds a header value as sent, trimmed, and without its auth scheme.
    pub fn add_header_value(&mut self, raw: &str) {
        self.add(raw);
        let trimmed = raw.trim();
        self.add(trimmed);
        if let Some((scheme, rest)) = trimmed.split_once(char::is_whitespace)
            && is_auth_scheme(scheme)
        {
            let credential = rest.trim();
            if !credential.contains(char::is_whitespace) {
                self.add(credential);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.forms.is_empty()
    }

    /// `text` with every known value replaced by `[redacted]`.
    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.hide(text, REDACTED, false)
    }

    /// `text` with every known value and everything shaped like a credential replaced by `[REDACTED]`.
    pub fn redact_with_shapes<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.hide(text, REDACTED_UPPERCASE, true)
    }

    fn hide<'a>(&self, text: &'a str, marker: &str, with_shapes: bool) -> Cow<'a, str> {
        let found = self.find(text, with_shapes);
        if found.is_empty() {
            return Cow::Borrowed(text);
        }
        let mut shown = spans::replace(text, found, marker).into_owned();
        if with_shapes {
            let again = self.find_shapes(&shown, &Offsets::default());
            shown = spans::replace(&shown, again, marker).into_owned();
        }
        // A marker can complete a known value or leave a short one standing alone.
        if self.is_in(&shown) {
            shown = marker.to_owned();
        }
        Cow::Owned(shown)
    }

    fn find(&self, text: &str, with_shapes: bool) -> Vec<Range<usize>> {
        let mut ends = Offsets::default();
        let mut found = Vec::new();
        for form in &self.forms {
            found.extend(cover(text, form, &mut ends));
        }
        if with_shapes {
            found.extend(self.find_shapes(text, &ends));
        }
        found
    }

    fn find_shapes(&self, text: &str, ends: &Offsets) -> Vec<Range<usize>> {
        shapes::credential_spans(text, ends, self.tokens_start_anywhere())
    }

    /// Replacing one value after the other gives a token a further start only through a hit that covers part of a marker.
    /// Such a value holds one of the marker's brackets, so with a bracket in any value every start counts.
    fn tokens_start_anywhere(&self) -> bool {
        self.forms.iter().any(|form| form.contains(['[', ']']))
    }

    fn is_in(&self, text: &str) -> bool {
        self.forms
            .iter()
            .any(|form| !cover(text, form, &mut Offsets::default()).is_empty())
    }
}

impl fmt::Debug for KnownValues {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KnownValues")
            .field("forms", &self.forms.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod random_tests;
#[cfg(test)]
mod tests;
