// SPDX-License-Identifier: AGPL-3.0-only
//! Secret scrubbing for everything the eval harness writes or surfaces.

use akort_redact::{KnownValues, is_secret_variable};

/// A shorter value is an ordinary word, not a secret.
const MIN_SECRET_LEN: usize = 8;

/// Replaces known secret values and well-known credential shapes with a marker.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    values: KnownValues,
}

impl Redactor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Redacts `value` raw and in its JSON-escaped forms (with and without `\/`), as stream-json carries it.
    #[must_use]
    pub fn with_secret(mut self, value: &str) -> Self {
        if value.len() >= MIN_SECRET_LEN {
            self.values.add(value);
        }
        self
    }

    /// Values of variables whose names look like credentials.
    pub fn from_vars(vars: impl IntoIterator<Item = (String, String)>) -> Self {
        vars.into_iter()
            .filter(|(name, _)| is_secret_variable(name))
            .fold(Self::new(), |redactor, (_, value)| {
                redactor.with_secret(&value)
            })
    }

    pub fn from_env() -> Self {
        Self::from_vars(std::env::vars())
    }

    pub fn scrub(&self, text: &str) -> String {
        self.values.redact_with_shapes(text).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_variable_is_hidden_even_if_its_value_looks_ordinary() {
        let vars = [
            ("DEPLOY_SECRET", "ordinary words 77"),
            ("GREETING", "other words 88"),
        ];
        let redactor =
            Redactor::from_vars(vars.map(|(name, value)| (name.to_owned(), value.to_owned())));
        assert_eq!(
            redactor.scrub("got ordinary words 77 and other words 88"),
            "got [REDACTED] and other words 88"
        );
        assert_eq!(
            Redactor::new().scrub("got ordinary words 77"),
            "got ordinary words 77"
        );
    }
}
