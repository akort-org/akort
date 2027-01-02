//! What each of the six earlier redactors hid, replayed from its own cases. Every secret here is made up.

mod captures;
mod gaps;
mod imported;
mod in_a_row;
mod review;
mod texts;
mod units;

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

/// The gate compares this number with the one it was promised.
#[track_caller]
fn assert_variants(cases: usize, promised: usize) {
    assert_eq!(cases, promised);
    println!("variants: {promised}");
}

#[derive(Debug)]
struct Shown {
    text: String,
    complete: bool,
}

/// What the import shows of `text`, after two checks that hold for every text: it is what the base shows with more of
/// it hidden and nothing else, and it is only complete if the base says so too.
#[track_caller]
fn redact(text: &str) -> Shown {
    let base = akort_redact::redact_session_text(text, PREFIXES);
    let shown = akort_redact::redact_imported_text(text, PREFIXES).expect("not too long");
    assert!(
        hides_more(&base.text, &shown.text),
        "{text:?}: {shown:?}, not {base:?}"
    );
    assert!(base.complete || !shown.complete, "{text:?}");
    Shown {
        text: shown.text,
        complete: shown.complete,
    }
}

/// Whether everything between the markers of `shown` stands in `base`, in the same order.
fn hides_more(base: &str, shown: &str) -> bool {
    let parts: Vec<&str> = shown.split(akort_redact::REDACTED).collect();
    // No text holds this sign, so nothing is found inside of a marker of the base.
    let hidden = base.replace(akort_redact::REDACTED, "\u{10ffff}");
    let [first, middle @ .., last] = parts.as_slice() else {
        return shown == base;
    };
    let Some(mut rest) = hidden
        .strip_prefix(first)
        .and_then(|rest| rest.strip_suffix(last))
    else {
        return false;
    };
    middle.iter().all(|part| {
        let Some(at) = rest.find(part) else {
            return false;
        };
        rest = &rest[at + part.len()..];
        true
    })
}

#[test]
fn the_check_finds_no_text_inside_of_a_marker() {
    let base = "password: [redacted] ok";
    assert!(hides_more(base, "password: [redacted]"));
    assert!(!hides_more(base, "password: [redacted]act[redacted] ok"));
    assert!(!hides_more(base, "password: made-up ok"));
}
