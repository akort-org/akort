//! What each of the six earlier redactors hid, replayed from its own cases. Every secret here is made up.

mod captures;
mod imported;
mod texts;

const PREFIXES: akort_redact::BearerPrefixes<'static> =
    akort_redact::BearerPrefixes::new(["akort-agent:", "akort-bridge:"]);

#[track_caller]
fn assert_hidden(shown: &str, secrets: &[&str]) {
    for secret in secrets {
        assert!(!shown.contains(secret), "{secret:?} is visible: {shown}");
    }
}

#[track_caller]
fn assert_kept(shown: &str, kept: &[&str]) {
    for text in kept {
        assert!(shown.contains(text), "{text:?} is gone: {shown}");
    }
}
