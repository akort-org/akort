use super::*;
use crate::matcher::STEPS;

fn known(values: &[&str]) -> KnownValues {
    let mut known = KnownValues::default();
    for value in values {
        known.add(value);
    }
    known
}

#[test]
fn a_short_value_inside_the_marker_does_not_hide_the_whole_text() {
    let known = known(&["a", "red", "ab[", "]ab"]);
    assert_eq!(known.redact("set red to 1"), "set [redacted] to 1");
}

#[test]
fn values_that_build_on_a_marker_take_linear_work() {
    let run = "a".repeat(20_000);
    let last = format!("[REDACTED]{run}X");
    let values = ["zzzzzzzz", "[REDACTED]a", &last];
    let text = format!("zzzzzzzz{run}{run}");
    let known = known(&values);
    let before = STEPS.get();
    assert_eq!(known.redact_with_shapes(&text), REDACTED_UPPERCASE);
    let steps = STEPS.get() - before;
    // Two searches per value, of the text and of the result, with at most two steps per byte.
    let searched =
        text.len() * values.len() + values.iter().map(|value| value.len()).sum::<usize>();
    assert!(steps > 0 && steps <= 2 * 2 * searched, "{steps} steps");
}
