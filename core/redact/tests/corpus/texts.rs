use std::borrow::Cow;

use akort_redact::{
    BearerPrefixes, KnownValues, REDACTED, REDACTED_UPPERCASE, bearer_spans, is_secret_variable,
    redact_bearers,
};

use crate::{PREFIXES, assert_hidden};

const AGENT: &str =
    "akort-agent:0198b1c0-7c2e-7a40-9d11-2a3b4c5d6e7f:00112233445566778899aabbccddeeff";
const BRIDGE: &str =
    "akort-bridge:0198b1c0-8d3f-7b51-ae22-3b4c5d6e7f80:ffeeddccbbaa99887766554433221100";

fn known(values: &[&str]) -> KnownValues {
    let mut known = KnownValues::default();
    for value in values {
        known.add(value);
    }
    known
}

#[test]
fn kernel() {
    for (text, shown) in [
        ("plain output".to_owned(), "plain output"),
        (
            format!("auth failed for {AGENT}; retry {AGENT}. done"),
            "auth failed for [redacted]; retry [redacted]. done",
        ),
        (
            format!("mixed {BRIDGE} then {AGENT} end"),
            "mixed [redacted] then [redacted] end",
        ),
        (
            format!("mixed {AGENT} then {BRIDGE} end"),
            "mixed [redacted] then [redacted] end",
        ),
        (
            format!("{{\"token\":\"{AGENT}\"}}"),
            "{\"token\":\"[redacted]\"}",
        ),
        (
            "token akort-agent:tok-1:a1b2c3d4 and akort-bridge:b-1:ffff.".to_owned(),
            "token [redacted] and [redacted].",
        ),
    ] {
        assert_eq!(redact_bearers(&text, PREFIXES), shown);
    }
    let lengths: Vec<usize> = bearer_spans(&format!("{BRIDGE} x {AGENT} {BRIDGE}"), PREFIXES)
        .map(|span| span.len())
        .collect();
    assert_eq!(lengths, [BRIDGE.len(), AGENT.len(), BRIDGE.len()]);

    // The kernel cuts after redacting; a bearer on its first cut must already be gone by then.
    let (head, tail) = ("x".repeat(4_085), "y".repeat(20_000));
    assert_eq!(
        redact_bearers(
            &format!("{head} akort-agent:tok-1:a1b2c3d4e5f6 {tail}"),
            PREFIXES
        ),
        format!("{head} [redacted] {tail}")
    );
    for (text, shown) in [
        ("short".to_owned(), "short".to_owned()),
        ("x".repeat(16_384), "x".repeat(16_384)),
        ("é".repeat(50_000), "é".repeat(50_000)),
        (
            "akort-agent:tok-1:a1b2c3d4 ".repeat(4_000),
            "[redacted] ".repeat(4_000),
        ),
    ] {
        let once = redact_bearers(&text, PREFIXES);
        assert_eq!(once, shown);
        assert_eq!(redact_bearers(&once, PREFIXES), shown);
    }
}

#[test]
#[should_panic(expected = "a bearer prefix is empty")]
fn an_empty_first_prefix_is_refused() {
    let _ = BearerPrefixes::new(["", "akort-bridge:"]);
}

#[test]
#[should_panic(expected = "a bearer prefix is empty")]
fn an_empty_second_prefix_is_refused() {
    let _ = BearerPrefixes::new(["akort-agent:", ""]);
}

/// Each row with the spans of the joined rows cut to it, which is how cross_read uses them.
fn redacted_rows(rows: &[&str]) -> Vec<String> {
    let stream = rows.concat();
    let spans: Vec<_> = bearer_spans(&stream, PREFIXES).collect();
    let mut start = 0;
    rows.iter()
        .map(|row| {
            let end = start + row.len();
            let mut shown = String::new();
            let mut copied = start;
            for span in &spans {
                if span.start < end && span.end > start {
                    shown.push_str(&stream[copied..span.start.max(start)]);
                    shown.push_str("[redacted]");
                    copied = span.end.min(end);
                }
            }
            shown.push_str(&stream[copied..end]);
            start = end;
            shown
        })
        .collect()
}

#[test]
fn cross_read() {
    assert_eq!(
        redacted_rows(&["a akort-ag", "ent:tok:0123", "4567 b"]),
        ["a [redacted]", "[redacted]", "[redacted] b"]
    );

    let run = 1 << 16;
    let (before, after) = ("z".repeat(run), "q".repeat(run));
    assert_eq!(
        redact_bearers(&format!("{before} {BRIDGE} {after}"), PREFIXES),
        format!("{before} [redacted] {after}")
    );
    assert_eq!(
        redact_bearers(&format!("{before}{AGENT}{after}"), PREFIXES),
        format!("{before}[redacted]")
    );
    let (bridge_head, bridge_tail) = BRIDGE.split_at(BRIDGE.len() / 2);
    assert_eq!(
        redacted_rows(&[
            &format!("{before} {bridge_head}"),
            &format!("{bridge_tail} {after}"),
        ]),
        [
            format!("{before} [redacted]"),
            format!("[redacted] {after}"),
        ]
    );
    assert_eq!(
        redacted_rows(&[
            &format!("{before}{}", &AGENT[..1]),
            &AGENT[1..AGENT.len() - 1],
            &format!("{}{after}", &AGENT[AGENT.len() - 1..]),
        ]),
        [
            format!("{before}[redacted]"),
            "[redacted]".to_owned(),
            "[redacted]".to_owned(),
        ]
    );
    for (row, shown) in [
        ("akort-agent:tok-1:abcd", "[redacted]"),
        ("tool-intact", "tool-intact"),
        ("spawn-intact", "spawn-intact"),
        ("approval-intact", "approval-intact"),
        ("marker-intact", "marker-intact"),
        ("akort-agent:tok-2:ef01", "[redacted]"),
        ("", ""),
        ("after-evidence", "after-evidence"),
        ("akort-agent:tok-3:2345", "[redacted]"),
        ("different-turn", "different-turn"),
        ("akort-agent:tok-4:6789", "[redacted]"),
        ("different-author", "different-author"),
        ("akort-agent:tok-5:aaaa", "[redacted]"),
        ("different-role", "different-role"),
        ("wake akort-agent:tok-sys:bbbb", "wake [redacted]"),
        ("independent-system-notice", "independent-system-notice"),
        ("prompt akort-agent:tok-own:cccc", "prompt [redacted]"),
        ("independent-owner-prompt", "independent-owner-prompt"),
    ] {
        assert_eq!(redacted_rows(&[row]), [shown]);
    }
    for (text, shown) in [
        (AGENT.to_owned(), "[redacted]"),
        (format!("wake {AGENT}"), "wake [redacted]"),
        (format!("prompt {BRIDGE}"), "prompt [redacted]"),
        (
            format!("leak {AGENT}\n{BRIDGE} tail"),
            "leak [redacted]\n[redacted] tail",
        ),
    ] {
        assert_eq!(redact_bearers(&text, PREFIXES), shown);
    }
}

#[test]
fn mcp_pool() {
    let cases: [(&[&str], &str, &str); 7] = [
        (
            &["api-key-made-up-value"],
            "rejected key api-key-made-up-value",
            "rejected key [redacted]",
        ),
        (
            &["Bearer abc123"],
            "header Bearer abc123 had invalid token abc123",
            "header [redacted] had invalid token [redacted]",
        ),
        (
            &["secret-token", "prefix-secret-token-suffix"],
            "outer=prefix-secret-token-suffix inner=secret-token",
            "outer=[redacted] inner=[redacted]",
        ),
        (
            &["", "tok", "1", "made-up-token"],
            "token tok failed on v1 line 1 in stock",
            "token [redacted] failed on v1 line [redacted] in stock",
        ),
        (
            &["made-up-session"],
            "unknown session made-up-session",
            "unknown session [redacted]",
        ),
        (&["  padded-value "], "saw padded-value.", "saw [redacted]."),
        (&["made-up-token"], "no secrets here", "no secrets here"),
    ];
    for (headers, text, shown) in cases {
        let mut secrets = KnownValues::default();
        for header in headers {
            secrets.add_header_value(header);
        }
        assert_eq!(secrets.redact(text), shown);
    }
    for scheme in ["bearer", "Basic", "TOKEN", "ApiKey", "api-key", "Digest"] {
        let mut secrets = KnownValues::default();
        secrets.add_header_value(&format!("{scheme} \t abc123"));
        assert_eq!(secrets.redact("got abc123"), "got [redacted]", "{scheme}");
    }

    let mut secrets = KnownValues::default();
    secrets.add_header_value("Bearer abc123");
    secrets.add_header_value("full-api-key-made-up");
    for (text, shown) in [
        (
            "auth Bearer abc123 key full-api-key-made-up",
            "auth [redacted] key [redacted]",
        ),
        (
            "saw full-api-key-made-up and abc123",
            "saw [redacted] and [redacted]",
        ),
        // Two field names of one object, which then become the same.
        ("abc123", "[redacted]"),
        ("full-api-key-made-up", "[redacted]"),
    ] {
        assert_eq!(secrets.redact(text), shown);
    }
    let normal = "an ordinary result";
    assert!(matches!(secrets.redact(normal), Cow::Borrowed(text) if text == normal));

    let mut none = KnownValues::default();
    none.add_header_value("");
    assert!(none.is_empty());
}

#[test]
fn evals() {
    let value = "hunter2-hunter2-hunter2";
    let scrub = |text: &str| known(&[value]).redact_with_shapes(text).into_owned();
    for (text, shown) in [
        (
            "a sk-live-1234567890 b tok_abcdefghij c /home/someone d abc",
            "a [REDACTED] b [REDACTED] c /home/someone d abc",
        ),
        (
            "key sk-ant-api03-AbCdEfGhIjKl header Authorization: Bearer abc.def-ghi_jkl token=hunter2-hunter2-hunter2",
            "key [REDACTED] header Authorization: Bearer [REDACTED] token=[REDACTED]",
        ),
        ("eyJhbGci.eyJzdWIi.c2lnbmF0", "[REDACTED]"),
        ("eyJhbGci.only-one-dot", "eyJhbGci.only-one-dot"),
        ("Basic bWFkZTp1cA==", "Basic [REDACTED]"),
        ("bearer: plain words", "bearer: plain words"),
    ] {
        assert_eq!(scrub(text), shown);
    }
    for prefix in [
        "sk-",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "AIza",
        "AKIA",
        "tok_",
    ] {
        assert_eq!(scrub(&format!("x={prefix}abcdefgh")), "x=[REDACTED]");
    }
    for pad in [0, 60, 399] {
        let padding = "a".repeat(pad);
        assert_eq!(
            scrub(&format!("{padding}{value}")),
            format!("{padding}[REDACTED]")
        );
    }

    // `/` and `+` continue a token for the importer but ended one here, so a secret may start after them.
    assert_hidden(&scrub("/srv/ghp_abcdefghijkl"), &["ghp_", "abcdefghijkl"]);
    assert_hidden(&scrub("x+eyJhbGci.eyJzdWIi.c2lnbmF0"), &["eyJ", "c2lnbmF0"]);
    assert_hidden(&scrub("x/Bearer made.up"), &["made.up"]);
    assert_hidden(&scrub("Bearer made/up+value"), &["made", "up", "value"]);
    assert_hidden(&scrub("Bearer bearer made.up"), &["made.up"]);
    assert_hidden(
        &scrub(&format!("zz{value}ghp_abcdefgh1234")),
        &[value, "ghp_", "1234"],
    );
    assert_hidden(&scrub(&format!("{value}bearer made.up")), &["made.up"]);

    let overlapping = known(&["abcdefgh", "ghijklmnopqr"]);
    assert_eq!(
        overlapping.redact_with_shapes("abcdefghijklmnopqr"),
        REDACTED_UPPERCASE
    );

    for name in [
        "ANTHROPIC_API_KEY",
        "session_token",
        "SHORT_SECRET",
        "DB_PASSWORD",
        "X_AUTH",
    ] {
        assert!(is_secret_variable(name), "{name}");
    }
    assert!(!is_secret_variable("HOME"));

    // No token rule knows this value, so only its variable's name can hide it.
    let mut from_variables = KnownValues::default();
    for (name, value) in [
        ("DEPLOY_SECRET", "ordinary words 77"),
        ("GREETING", "hello 88"),
    ] {
        if is_secret_variable(name) {
            from_variables.add(value);
        }
    }
    let text = "got ordinary words 77 and hello 88";
    assert_eq!(
        from_variables.redact_with_shapes(text),
        "got [REDACTED] and hello 88"
    );
    assert_eq!(KnownValues::default().redact_with_shapes(text), text);
    assert_hidden(&format!("{:?}", known(&[value])), &["hunter2"]);
}

#[test]
fn a_json_escaped_secret_is_hidden() {
    let secret = r#"esc"aped\cred/value-0123456789"#;
    let json = serde_json::json!({ "log": secret }).to_string();
    let slashed = json.replace('/', "\\/");
    for text in [secret, &json, &slashed] {
        for shown in [
            known(&[secret]).redact(text),
            known(&[secret]).redact_with_shapes(text),
        ] {
            assert_hidden(&shown, &["aped", "cred", "0123456789"]);
        }
    }

    let quote_last = r#"made-up-secret""#;
    let cut_in_the_escape = r#"{"log":"made-up-secret\"#;
    assert_eq!(
        known(&[quote_last]).redact(cut_in_the_escape),
        r#"{"log":"[redacted]"#
    );
}

const LONG: &str = "fake-long-value-0123456789";

#[test]
fn a_known_value_completed_by_a_marker_hides_the_whole_text() {
    for (values, text) in [
        (vec![LONG, "abc[REDACTED]def"], format!("abc{LONG}def")),
        (vec![LONG, "abcdef[REDA"], format!("xabcdef{LONG} tail")),
        (vec![LONG, "CTED]abcdef"], format!("head {LONG}abcdefx")),
        (
            vec!["short-value", "abc[REDACTED]def-and-much-more"],
            "abcshort-valuedef-and-much-more".to_owned(),
        ),
        (vec![LONG, "ab[REDACTED]"], format!("x ababab{LONG}")),
        (
            vec![LONG, "left-secret-one", "ab[REDACTED]-[REDACTED]cd"],
            format!("ab{LONG}-left-secret-onecd"),
        ),
        (
            vec![LONG, "abc[REDACTED]def"],
            format!("abc{LONG}defghp_abcdefgh"),
        ),
    ] {
        assert_eq!(
            known(&values).redact_with_shapes(&text),
            REDACTED_UPPERCASE,
            "{text}"
        );
    }
    assert_eq!(
        known(&[LONG, "abc[redacted]def"]).redact(&format!("abc{LONG}def")),
        REDACTED
    );
}

#[test]
fn a_short_value_that_a_marker_leaves_alone_hides_the_whole_text() {
    let known = known(&[LONG, "7"]);
    for text in [format!("7{LONG}"), format!("{LONG}7")] {
        assert_eq!(known.redact(&text), REDACTED, "{text}");
        assert_eq!(
            known.redact_with_shapes(&text),
            REDACTED_UPPERCASE,
            "{text}"
        );
    }
    assert_eq!(known.redact(&format!("x7 {LONG} x7")), "x7 [redacted] x7");
}

#[test]
fn a_value_that_holds_a_marker_changes_nothing_where_it_is_not_completed() {
    for (values, text, shown) in [
        (
            vec![LONG, "abc[REDACTED]def"],
            format!("abc {LONG} def"),
            "abc [REDACTED] def",
        ),
        (
            vec!["abc[REDACTED]def"],
            "abc ghp_abcdefgh def".to_owned(),
            "abc [REDACTED] def",
        ),
        // The old code also hid the harmless `a` and `def` here.
        (
            vec![LONG, "abc[REDACTED]def", "bcfake-long"],
            format!("abc{LONG}def"),
            "a[REDACTED]def",
        ),
    ] {
        assert_eq!(known(&values).redact_with_shapes(&text), shown, "{text}");
    }
    let known = known(&[LONG, "abc[redacted]def"]);
    let clean = "abc and def, nothing secret";
    for shown in [known.redact(clean), known.redact_with_shapes(clean)] {
        assert!(matches!(shown, Cow::Borrowed(text) if text == clean));
    }
}

#[test]
fn a_token_right_after_overlapping_values_is_hidden() {
    assert_eq!(
        known(&[LONG, "23456789gh"]).redact_with_shapes(&format!("{LONG}ghp_abcdefgh")),
        REDACTED_UPPERCASE
    );
    assert_eq!(
        known(&[LONG, "[REDACTED]gh", "23456789g"])
            .redact_with_shapes(&format!("{LONG}ghghp_abcdefgh")),
        "[REDACTED]h[REDACTED]"
    );
}

#[test]
fn a_bracket_in_a_value_lets_tokens_start_inside_words() {
    let with_bracket = known(&["made[up]secret", "{\"list\":[1]}"]);
    assert_eq!(
        with_bracket.redact("a made[up]secret b {\"list\":[1]} c"),
        "a [redacted] b [redacted] c"
    );
    assert_eq!(
        with_bracket.redact_with_shapes("a made[up]secret b task-management c"),
        "a [REDACTED] b ta[REDACTED] c"
    );
    assert_eq!(
        known(&[LONG]).redact_with_shapes("b task-management c"),
        "b task-management c"
    );
}

#[test]
fn a_value_of_equal_bytes_leaves_nothing_of_a_longer_run() {
    let text = format!("x {} y", "a".repeat(1_000));
    assert_eq!(known(&[&"a".repeat(64)]).redact(&text), "x [redacted] y");
}
