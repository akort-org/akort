use super::*;

/// The kept head and tail around the marker, and the count the marker names.
fn parts(stored: &str) -> (&str, usize, &str) {
    let (head, rest) = stored.split_once("\n[… ").expect("a marker");
    let (count, tail) = rest.split_once(" bytes left out …]\n").expect("a marker");
    (head, count.parse().expect("a count"), tail)
}

#[test]
fn a_text_at_the_limit_is_kept_whole_and_one_byte_more_is_cut() {
    let at_limit = "x".repeat(16_384);
    assert_eq!(stored_output(&at_limit), at_limit);

    let stored = stored_output(&"x".repeat(16_385));
    assert!(stored.len() <= 16_384, "{}", stored.len());
    let (head, left_out, tail) = parts(&stored);
    assert_eq!(head.len(), 4_096);
    assert_eq!(head.len() + left_out + tail.len(), 16_385);
    assert_eq!(stored_output(""), "");
}

#[test]
fn both_cuts_fall_on_character_boundaries() {
    for character in ["é", "€", "🦀"] {
        for shift in 0..character.len() {
            for end in 0..character.len() {
                let text = format!(
                    "{}{}{}",
                    "x".repeat(shift),
                    character.repeat(20_000),
                    "y".repeat(end)
                );
                let stored = stored_output(&text);
                let (head, left_out, tail) = parts(&stored);
                assert!(text.starts_with(head) && text.ends_with(tail));
                assert_eq!(head.len() + left_out + tail.len(), text.len());
                assert!(stored.len() <= 16_384);
                assert!(stored.len() > 16_384 - 2 * character.len() - 8);
            }
        }
    }
}

#[test]
fn a_second_pass_changes_nothing() {
    let bearer = "akort-agent:tok-1:a1b2c3d4 ";
    for text in [
        "short".to_owned(),
        "x".repeat(16_384),
        "é".repeat(50_000),
        bearer.repeat(4_000),
    ] {
        let once = stored_output(&text);
        assert_eq!(stored_output(&once), once);
    }
}

#[test]
fn bearers_are_redacted_before_the_text_is_cut() {
    let stored = stored_output("token akort-agent:tok-1:a1b2c3d4 and akort-bridge:b-1:ffff.");
    assert_eq!(stored, "token [redacted] and [redacted].");

    // The bearer lies across the first cut, where a cut made first would keep half of it.
    let bearer = "akort-agent:tok-1:a1b2c3d4e5f6";
    let long = format!("{} {bearer} {}", "x".repeat(4_085), "y".repeat(20_000));
    let stored = stored_output(&long);
    assert!(!stored.contains("akort-") && !stored.contains("a1b2"));
}
