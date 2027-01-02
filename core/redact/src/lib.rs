//! Secret redaction rules: one set of rules for text, and one entry point per use.
//!
//! | use | entry point |
//! |---|---|
//! | kernel and everything that reads its bearers | [`redact_bearers`], [`bearer_spans`] |
//! | external MCP servers | [`KnownValues::redact`] |
//! | evals | [`KnownValues::redact_with_shapes`] |
//! | imported sessions | [`redact_session_text`] |
//! | browser captures | [`is_sensitive_header`], [`redact_header`], [`redact_url`] |

mod bearer;
mod browser;
mod fields;
mod matcher;
mod names;
mod scan;
mod session;
mod shapes;
mod spans;
mod values;

pub use bearer::{BearerPrefixes, bearer_spans, is_bearer_char, redact_bearers};
pub use browser::{is_sensitive_header, redact_header, redact_url};
pub use names::{is_secret_variable, is_sensitive_field};
pub use session::{Scrubbed, redact_session_text};
pub use values::KnownValues;

/// What stands in place of a secret in transcripts, tool outputs and errors.
pub const REDACTED: &str = "[redacted]";
/// What stands in place of a secret in eval reports and browser captures.
pub const REDACTED_UPPERCASE: &str = "[REDACTED]";
