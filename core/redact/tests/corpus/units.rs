//! Keys, bearers, logins and JSON objects directly beside names, flags, quotes and tokens.

use crate::{assert_hidden, assert_variants, redact};

const KEY: &str = "-----BEGIN PRIVATE KEY-----\nmoon-1\n-----END PRIVATE KEY-----";
const BEARER: &str = "akort-agent:moon-2:00ff";
const LOGIN: &str = "https://u:moon-3@";
const OBJECT: &str = "{\"token\":\"moon-4\",\"a\":1}";

/// Everything called `moon` is a secret.
#[track_caller]
fn hides_moons(text: &str) {
    assert_hidden(&redact(text).text, &["moon"]);
}

#[test]
fn a_secret_directly_behind_a_unit_is_hidden() {
    let behind = [
        "--password moon-77",
        "password: moon-77",
        "password=moon-77",
        "\"password\": \"moon-77\"",
        "'token':'moon-77'",
        "sk-moon77abcdef",
        "Bearer moon-77",
        "é--password moon-77",
        "\u{2003}password: moon-77",
        "🦀sk-moon77abcdef",
    ];
    assert_variants(behind.len() * 3, 30);
    for unit in [KEY, LOGIN, OBJECT] {
        for text in behind {
            hides_moons(&format!("{unit}{text}"));
        }
    }
}

/// A bearer goes on through letters, digits, `-` and `:`, so a name directly behind it belongs to it.
#[test]
fn a_secret_behind_a_bearer_and_a_sign_is_hidden() {
    let behind = [
        " --password moon-77",
        "\"password\": \"moon-77\"",
        "é--password moon-77",
        "🦀password: moon-77",
        "/sk-moon77abcdef",
        "+Bearer moon-77",
    ];
    assert_variants(behind.len(), 6);
    for text in behind {
        hides_moons(&format!("{BEARER}{text}"));
    }
}

#[test]
fn a_unit_directly_behind_a_name_or_a_token_is_hidden() {
    let before = [
        "password:",
        "password: ",
        "--password ",
        "password=",
        "token:\"",
        "'token': '",
        "sk-moon77abcdef",
        "Bearer ",
        "é",
        "🦀",
    ];
    assert_variants(before.len() * 4, 40);
    for unit in [KEY, BEARER, LOGIN, OBJECT] {
        for text in before {
            hides_moons(&format!("{text}{unit}"));
            hides_moons(&format!("{text}{unit}\nafter"));
        }
    }
}

/// Places where one rule meets what another one hid.
#[test]
fn what_one_rule_needs_to_know_of_another() {
    let cases = [
        // A quote inside of a key closes no value.
        (
            "password: \"a -----BEGIN PRIVATE KEY-----\nx\"\n-----END PRIVATE KEY-----\nb\" c",
            "password: \"[redacted]\" c",
            true,
        ),
        // A name inside of a login or a bearer is none.
        (
            "https://token:x@host/page more",
            "https://[redacted]@host/page more",
            true,
        ),
        ("akort-agent:my-token:00ff more", "[redacted] more", true),
        // Two names of an object that become the same both stay.
        (
            "{\"ghp_abcdefgh1\":1,\"ghp_abcdefgh2\":2}",
            "{\"[redacted]\":1,\"[redacted]\":2}",
            true,
        ),
        // A name inside of a quoted value reaches beyond its closing quote.
        ("password:\"x token: a\" b", "password:[redacted]", false),
        // The word behind an object is a word of its own.
        (
            "{\"a\":1}--password moon",
            "{\"a\":1}--password [redacted]",
            true,
        ),
    ];
    assert_variants(cases.len(), 6);
    for (text, shown, complete) in cases {
        let scrubbed = redact(text);
        assert_eq!(
            (scrubbed.text.as_str(), scrubbed.complete),
            (shown, complete),
            "{text}"
        );
    }
    // A real line end makes the JSON around a key invalid.
    hides_moons(
        "{\"token\":{\"a\":\"moon-1\"},\"k\":\"-----BEGIN PRIVATE KEY-----\nmoon-2\n-----END PRIVATE KEY-----\"}",
    );
}

/// An object inside of something hidden is plain text: its quotes close an open value, and its names are read.
#[test]
fn an_object_inside_of_an_open_quoted_value_proves_no_end() {
    let hidden = ("password: [redacted]", false);
    let cases = [
        (r#"password: "a {"b":"c"} d" e"#, hidden),
        ("password: \"a {\"b\":\n\"c\"} d\" e", hidden),
        (r#"password: "a {"b":"c"} d"#, hidden),
        (r#"password: 'a {"b":"c"} d"#, hidden),
        // No quote of this kind stands in the object, so the value ends where it ends.
        (
            r#"password: 'a {"b":"c"} d' e"#,
            ("password: '[redacted]' e", true),
        ),
        (r#"password: "a {"b":"c"} token: moon-1" moon-2"#, hidden),
        (r#"password: "a {"b":"c"} token=moon-1" moon-2"#, hidden),
        (r#"password: "a {"b":"c"} --token moon-1" moon-2"#, hidden),
        (r#"password: 'a {"b":"c'd"} token: moon-1' moon-2"#, hidden),
        (r#"password: "a {"b":"c\"d"} token: moon-1" moon-2"#, hidden),
    ];
    assert_variants(cases.len(), 10);
    for (text, (shown, complete)) in cases {
        let scrubbed = redact(text);
        assert_eq!(
            (scrubbed.text.as_str(), scrubbed.complete),
            (shown, complete),
            "{text}"
        );
    }
}

/// The base read on at these places, found a name and hid its value.
#[test]
fn a_name_is_found_wherever_the_base_found_it() {
    let cases = [
        // In an object that starts on a hidden line.
        "password: x {\"a\":1,\n\"token\": 5} moon",
        "--password x {\"a\":1,\r\n\"token\": 5} moon",
        // Behind it, although a quote in it closes only there.
        "password=x {\"k\":\n\"token: 'a\"} token: q' moon",
        // In an object inside of a quoted value, with a blank behind a quote.
        r#"password: 'a {"b":"c' token: x"} moon"#,
        r#"password: "a {" token: x":1} moon"#,
        // In the value of a name that the base did not know.
        "\"pa\\x\": \"b\ntoken: c\" moon",
    ];
    assert_variants(cases.len(), 6);
    for text in cases {
        hides_moons(text);
        hides_moons(&format!("{text}\nafter"));
    }
}

#[test]
fn an_apostrophe_in_an_object_costs_no_name_behind_it() {
    let scrubbed = redact(r#"{"a":"it's"} 'password': moon"#);
    assert_eq!(scrubbed.text, r#"{"a":"it's"} 'password': [redacted]"#);
    assert!(scrubbed.complete);
}

/// An object that is reached in the open is read as JSON, so its strings are judged by all rules.
#[test]
fn every_rule_reads_the_strings_of_an_object_in_the_open() {
    let cases = [
        ("see akort-agent:moon:00ff now", "see [redacted] now"),
        ("https://u:moon@h.test/x", "https://[redacted]@h.test/x"),
        ("use sk-moon77abcdef now", "use [redacted] now"),
        ("Bearer moon now", "Bearer [redacted] now"),
        ("password=moon", "password=[redacted]"),
    ];
    assert_variants(cases.len(), 5);
    for (string, shown) in cases {
        let scrubbed = redact(&format!("a {{\"b\":\"{string}\"}} c"));
        assert_eq!(scrubbed.text, format!("a {{\"b\":\"{shown}\"}} c"));
        assert!(scrubbed.complete, "{string}");
    }
}

/// An escaped tab or line end in a JSON string ends no address; the base read the escape and hid the login.
#[test]
fn an_escape_in_a_json_string_ends_no_login() {
    let cases = ["\\tname:moon", "\\nmoon", "\\rname:moon", "u:\\tmoon"];
    assert_variants(cases.len(), 4);
    for login in cases {
        hides_moons(&format!("{{\"u\":\"x://{login}@h\"}}"));
    }
    // In plain text a real line end does end it, as before.
    let plain = "see https://a.test\nname@h.test";
    assert_eq!(redact(plain).text, plain);
}

#[test]
fn a_long_quoted_text_with_a_sign_is_no_name() {
    for length in [10, 2_000] {
        let text = format!("ok \"{} a token=b\" : moon", "w".repeat(length));
        let scrubbed = redact(&text);
        assert_eq!(
            (scrubbed.text.as_str(), scrubbed.complete),
            ("ok [redacted]", false)
        );
    }
}
